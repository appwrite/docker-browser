use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use url::Url;

const VALID_TIMEZONE_REGIONS: &[&str] = &[
    "Africa",
    "America",
    "Antarctica",
    "Arctic",
    "Asia",
    "Atlantic",
    "Australia",
    "Europe",
    "Indian",
    "Pacific",
    "UTC",
];

fn validate_timezone(tz: &str) -> Result<(), String> {
    let Some((region, place)) = tz.split_once('/') else {
        return Err(
            "Must be a valid IANA timezone identifier (e.g., 'America/New_York', 'Europe/London', 'Asia/Tokyo')"
                .to_string(),
        );
    };
    if !VALID_TIMEZONE_REGIONS.contains(&region)
        || place.is_empty()
        || !place.bytes().all(|b| b.is_ascii_alphabetic() || b == b'_')
    {
        return Err(
            "Must be a valid IANA timezone identifier (e.g., 'America/New_York', 'Europe/London', 'Asia/Tokyo')"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_url(raw: &str) -> Result<(), String> {
    Url::parse(raw)
        .map(|_| ())
        .map_err(|_| "Invalid url".to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Light,
    Dark,
}

impl Theme {
    pub fn as_str(self) -> &'static str {
        match self {
            Theme::Light => "light",
            Theme::Dark => "dark",
        }
    }
}

/// Supported screenshot output formats.
/// `webp` is intentionally excluded: Playwright rejected it with HTTP 400 and
/// `tests/e2e/endpoints.test.ts` explicitly asserts `format: "webp"` returns 400.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Png,
    Jpeg,
}

impl ImageFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg => "jpeg",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            ImageFormat::Png => "image/png",
            ImageFormat::Jpeg => "image/jpeg",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitUntil {
    Load,
    #[serde(rename = "domcontentloaded")]
    DomContentLoaded,
    #[serde(rename = "networkidle")]
    NetworkIdle,
    Commit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Permission {
    Geolocation,
    Camera,
    Microphone,
    Notifications,
    ClipboardRead,
    ClipboardWrite,
    PaymentHandler,
    Midi,
    Usb,
    Serial,
    Bluetooth,
    PersistentStorage,
    Accelerometer,
    Gyroscope,
    Magnetometer,
    AmbientLightSensor,
    BackgroundSync,
    BackgroundFetch,
    IdleDetection,
    PeriodicBackgroundSync,
    Push,
    SpeakerSelection,
    StorageAccess,
    TopLevelStorageAccess,
    WindowManagement,
    LocalFonts,
    DisplayCapture,
    Nfc,
    ScreenWakeLock,
    WebShare,
    XrSpatialTracking,
}

impl Permission {
    /// Maps a W3C permission name to Chromium CDP `Browser.PermissionType`.
    pub fn to_cdp_name(self) -> Option<&'static str> {
        match self {
            Permission::Geolocation => Some("geolocation"),
            Permission::Camera => Some("videoCapture"),
            Permission::Microphone => Some("audioCapture"),
            Permission::Notifications => Some("notifications"),
            Permission::ClipboardRead => Some("clipboardReadWrite"),
            Permission::ClipboardWrite => Some("clipboardSanitizedWrite"),
            Permission::PaymentHandler => Some("paymentHandler"),
            Permission::Midi => Some("midi"),
            Permission::BackgroundSync => Some("backgroundSync"),
            Permission::BackgroundFetch => Some("backgroundFetch"),
            Permission::IdleDetection => Some("idleDetection"),
            Permission::PeriodicBackgroundSync => Some("periodicBackgroundSync"),
            Permission::Accelerometer
            | Permission::Gyroscope
            | Permission::Magnetometer
            | Permission::AmbientLightSensor => Some("sensors"),
            Permission::PersistentStorage => Some("durableStorage"),
            Permission::WindowManagement => Some("windowManagement"),
            Permission::LocalFonts => Some("localFonts"),
            Permission::DisplayCapture => Some("displayCapture"),
            Permission::Nfc => Some("nfc"),
            Permission::ScreenWakeLock => Some("wakeLockScreen"),
            Permission::StorageAccess => Some("storageAccess"),
            Permission::TopLevelStorageAccess => Some("topLevelStorageAccess"),
            Permission::Push => Some("notifications"),
            Permission::Usb
            | Permission::Serial
            | Permission::Bluetooth
            | Permission::SpeakerSelection
            | Permission::WebShare
            | Permission::XrSpatialTracking => None,
        }
    }
}

// Keep enum exact without extra variants — remove unused Sensors_ placeholder via clean match below.

#[derive(Debug, Clone, Deserialize)]
pub struct Viewport {
    #[serde(default = "default_viewport_width")]
    pub width: u32,
    #[serde(default = "default_viewport_height")]
    pub height: u32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: default_viewport_width(),
            height: default_viewport_height(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Clip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Geolocation {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: Option<f64>,
}

fn default_theme() -> Theme {
    Theme::Light
}
fn default_format() -> ImageFormat {
    ImageFormat::Png
}
fn default_quality() -> u8 {
    90
}
fn default_wait_until() -> WaitUntil {
    WaitUntil::DomContentLoaded
}
fn default_timeout() -> u64 {
    30_000
}
fn default_scale_factor() -> f64 {
    1.0
}
fn default_viewport_width() -> u32 {
    1280
}
fn default_viewport_height() -> u32 {
    720
}
fn default_true() -> bool {
    true
}
fn default_lighthouse_viewport() -> LighthouseViewport {
    LighthouseViewport::Mobile
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotRequest {
    pub url: String,
    #[serde(default = "default_theme")]
    pub theme: Theme,
    pub themes: Option<Vec<Theme>>,
    pub headers: Option<HashMap<String, serde_json::Value>>,
    #[serde(default)]
    pub sleep: u64,
    pub viewport: Option<Viewport>,
    #[serde(default = "default_format")]
    pub format: ImageFormat,
    #[serde(default = "default_quality")]
    pub quality: u8,
    #[serde(default)]
    pub full_page: bool,
    pub clip: Option<Clip>,
    pub user_agent: Option<String>,
    pub locale: Option<String>,
    pub timezone_id: Option<String>,
    pub geolocation: Option<Geolocation>,
    pub permissions: Option<Vec<Permission>>,
    #[serde(default = "default_wait_until")]
    pub wait_until: WaitUntil,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default = "default_scale_factor")]
    pub device_scale_factor: f64,
    #[serde(default)]
    pub has_touch: bool,
    #[serde(default)]
    pub is_mobile: bool,
}

impl ScreenshotRequest {
    pub fn validate(&self) -> Result<(), String> {
        validate_url(&self.url)?;

        if let Some(ref themes) = self.themes {
            if themes.is_empty() || themes.len() > 2 {
                return Err("themes must contain 1 or 2 entries.".to_string());
            }
            if themes.len() == 2 && themes[0] == themes[1] {
                return Err("themes must not contain duplicates.".to_string());
            }
        }

        if self.sleep > 60_000 {
            return Err("sleep must be between 0 and 60000.".to_string());
        }

        if let Some(ref vp) = self.viewport {
            if vp.width < 1 || vp.width > 3840 {
                return Err("viewport.width must be between 1 and 3840.".to_string());
            }
            if vp.height < 1 || vp.height > 2160 {
                return Err("viewport.height must be between 1 and 2160.".to_string());
            }
        }

        if self.quality > 100 {
            return Err("quality must be between 0 and 100.".to_string());
        }

        if let Some(ref clip) = self.clip {
            if !clip.x.is_finite() || clip.x < 0.0 || !clip.y.is_finite() || clip.y < 0.0 {
                return Err("clip.x and clip.y must be >= 0.".to_string());
            }
            if !clip.width.is_finite()
                || clip.width < 1.0
                || !clip.height.is_finite()
                || clip.height < 1.0
            {
                return Err("clip.width and clip.height must be >= 1.".to_string());
            }
        }

        if let Some(ref tz) = self.timezone_id {
            validate_timezone(tz)?;
        }

        if let Some(ref geo) = self.geolocation {
            if !geo.latitude.is_finite() || geo.latitude < -90.0 || geo.latitude > 90.0 {
                return Err("geolocation.latitude must be between -90 and 90.".to_string());
            }
            if !geo.longitude.is_finite() || geo.longitude < -180.0 || geo.longitude > 180.0 {
                return Err("geolocation.longitude must be between -180 and 180.".to_string());
            }
            if let Some(acc) = geo.accuracy
                && (!acc.is_finite() || acc < 0.0)
            {
                return Err("geolocation.accuracy must be >= 0.".to_string());
            }
        }

        if self.timeout > 120_000 {
            return Err("timeout must be between 0 and 120000.".to_string());
        }

        if !self.device_scale_factor.is_finite()
            || self.device_scale_factor < 0.1
            || self.device_scale_factor > 3.0
        {
            return Err("deviceScaleFactor must be between 0.1 and 3.".to_string());
        }

        Ok(())
    }

    pub fn string_headers(&self) -> HashMap<String, String> {
        headers_to_strings(self.headers.as_ref())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LighthouseViewport {
    Mobile,
    Desktop,
}

impl LighthouseViewport {
    pub fn as_str(self) -> &'static str {
        match self {
            LighthouseViewport::Mobile => "mobile",
            LighthouseViewport::Desktop => "desktop",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LighthouseThresholds {
    #[serde(default)]
    pub performance: f64,
    #[serde(default)]
    pub accessibility: f64,
    #[serde(default, rename = "best-practices")]
    pub best_practices: f64,
    #[serde(default)]
    pub seo: f64,
    #[serde(default)]
    pub pwa: f64,
}

impl LighthouseThresholds {
    fn validate(&self) -> Result<(), String> {
        for (name, val) in [
            ("performance", self.performance),
            ("accessibility", self.accessibility),
            ("best-practices", self.best_practices),
            ("seo", self.seo),
            ("pwa", self.pwa),
        ] {
            if !val.is_finite() || !(0.0..=100.0).contains(&val) {
                return Err(format!("thresholds.{name} must be between 0 and 100."));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LighthouseRequest {
    pub url: String,
    #[serde(default = "default_lighthouse_viewport")]
    pub viewport: LighthouseViewport,
    #[serde(default = "default_true")]
    pub json: bool,
    #[serde(default)]
    pub html: bool,
    #[serde(default)]
    pub csv: bool,
    #[serde(default = "default_theme")]
    pub theme: Theme,
    pub headers: Option<HashMap<String, serde_json::Value>>,
    pub user_agent: Option<String>,
    pub locale: Option<String>,
    pub timezone_id: Option<String>,
    pub permissions: Option<Vec<Permission>>,
    pub thresholds: Option<LighthouseThresholds>,
    #[serde(default = "default_wait_until")]
    pub wait_until: WaitUntil,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
}

impl LighthouseRequest {
    pub fn validate(&self) -> Result<(), String> {
        validate_url(&self.url)?;
        if let Some(ref tz) = self.timezone_id {
            validate_timezone(tz)?;
        }
        if let Some(ref thresholds) = self.thresholds {
            thresholds.validate()?;
        }
        if self.timeout > 120_000 {
            return Err("timeout must be between 0 and 120000.".to_string());
        }
        Ok(())
    }

    pub fn string_headers(&self) -> HashMap<String, String> {
        headers_to_strings(self.headers.as_ref())
    }
}

fn headers_to_strings(
    headers: Option<&HashMap<String, serde_json::Value>>,
) -> HashMap<String, String> {
    let Some(map) = headers else {
        return HashMap::new();
    };
    map.iter()
        .filter_map(|(k, v)| {
            let val = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => return None,
                other => other.to_string(),
            };
            Some((k.clone(), val))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_screenshot(json: &str) -> Result<ScreenshotRequest, String> {
        let req: ScreenshotRequest = serde_json::from_str(json).map_err(|e| e.to_string())?;
        req.validate()?;
        Ok(req)
    }

    fn parse_lighthouse(json: &str) -> Result<LighthouseRequest, String> {
        let req: LighthouseRequest = serde_json::from_str(json).map_err(|e| e.to_string())?;
        req.validate()?;
        Ok(req)
    }

    #[test]
    fn screenshot_defaults_and_validation() {
        let req = parse_screenshot(r#"{"url":"https://example.com"}"#).unwrap();
        assert_eq!(req.theme, Theme::Light);
        assert_eq!(req.format, ImageFormat::Png);
        assert!(!req.full_page);
        assert_eq!(req.quality, 90);
        assert_eq!(req.wait_until, WaitUntil::DomContentLoaded);
        assert_eq!(req.timeout, 30_000);
        assert_eq!(req.sleep, 0);
        assert_eq!(req.device_scale_factor, 1.0);
        assert!(req.themes.is_none());

        assert!(parse_screenshot(r#"{"url":"not-a-url"}"#).is_err());
        assert!(parse_screenshot(r#"{"url":"https://example.com","theme":"invalid"}"#).is_err());
        assert!(parse_screenshot(r#"{"url":"https://example.com","format":"webp"}"#).is_err());
        assert!(parse_screenshot(r#"{"url":"https://example.com","format":"gif"}"#).is_err());
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","format":"jpeg","quality":100}"#)
                .is_ok()
        );
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","format":"jpeg","quality":101}"#)
                .is_err()
        );
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","viewport":{"width":1,"height":1}}"#)
                .is_ok()
        );
        assert!(
            parse_screenshot(
                r#"{"url":"https://example.com","viewport":{"width":3840,"height":2160}}"#
            )
            .is_ok()
        );
        assert!(
            parse_screenshot(
                r#"{"url":"https://example.com","viewport":{"width":3841,"height":1080}}"#
            )
            .is_err()
        );
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","viewport":{"width":0,"height":0}}"#)
                .is_err()
        );
        assert!(parse_screenshot(r#"{"url":"https://example.com","sleep":60000}"#).is_ok());
        assert!(parse_screenshot(r#"{"url":"https://example.com","sleep":60001}"#).is_err());
        assert!(parse_screenshot(r#"{"url":"https://example.com","sleep":-1}"#).is_err());
        assert!(parse_screenshot(r#"{"url":"https://example.com","timeout":120000}"#).is_ok());
        assert!(parse_screenshot(r#"{"url":"https://example.com","timeout":120001}"#).is_err());
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","deviceScaleFactor":0.1}"#).is_ok()
        );
        assert!(parse_screenshot(r#"{"url":"https://example.com","deviceScaleFactor":3}"#).is_ok());
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","deviceScaleFactor":0.09}"#).is_err()
        );
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","deviceScaleFactor":3.1}"#).is_err()
        );
        assert!(
            parse_screenshot(
                r#"{"url":"https://example.com","geolocation":{"latitude":-90,"longitude":180}}"#
            )
            .is_ok()
        );
        assert!(
            parse_screenshot(
                r#"{"url":"https://example.com","geolocation":{"latitude":91,"longitude":0}}"#
            )
            .is_err()
        );
        assert!(
            parse_screenshot(
                r#"{"url":"https://example.com","clip":{"x":0,"y":0,"width":1,"height":1}}"#
            )
            .is_ok()
        );
        assert!(
            parse_screenshot(
                r#"{"url":"https://example.com","clip":{"x":0,"y":0,"width":0,"height":10}}"#
            )
            .is_err()
        );
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","timezoneId":"America/New_York"}"#)
                .is_ok()
        );
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","timezoneId":"UTC/GMT"}"#).is_ok()
        );
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","timezoneId":"InvalidTimezone"}"#)
                .is_err()
        );
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","timezoneId":"America"}"#).is_err()
        );

        // Dual themes
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","themes":["light","dark"]}"#).is_ok()
        );
        assert!(parse_screenshot(r#"{"url":"https://example.com","themes":["dark"]}"#).is_ok());
        assert!(parse_screenshot(r#"{"url":"https://example.com","themes":[]}"#).is_err());
        assert!(
            parse_screenshot(r#"{"url":"https://example.com","themes":["light","light"]}"#)
                .is_err()
        );
    }

    #[test]
    fn lighthouse_defaults_and_validation() {
        let req = parse_lighthouse(r#"{"url":"https://example.com","viewport":"mobile"}"#).unwrap();
        assert_eq!(req.theme, Theme::Light);
        assert!(req.json);
        assert!(!req.html);
        assert!(!req.csv);
        assert_eq!(req.wait_until, WaitUntil::DomContentLoaded);
        assert_eq!(req.timeout, 30_000);

        assert!(parse_lighthouse(r#"{"url":"https://example.com","viewport":"desktop"}"#).is_ok());
        assert!(parse_lighthouse(r#"{"url":"https://example.com","viewport":"tablet"}"#).is_err());
        assert!(
            parse_lighthouse(r#"{"url":"https://example.com","thresholds":{"performance":90}}"#)
                .is_ok()
        );
        assert!(
            parse_lighthouse(r#"{"url":"https://example.com","thresholds":{"performance":101}}"#)
                .is_err()
        );
        assert!(
            parse_lighthouse(r#"{"url":"https://example.com","thresholds":{"performance":-1}}"#)
                .is_err()
        );
        assert!(
            parse_lighthouse(r#"{"url":"https://example.com","waitUntil":"complete"}"#).is_err()
        );
    }
}
