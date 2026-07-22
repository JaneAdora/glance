//! Claude usage data: reads the local OAuth token and fetches live limit
//! gauges from the same endpoint the Claude Code `/usage` view uses.
//! The network call is isolated in `fetch`; everything else is pure.
use crate::theme;
use ratatui::style::Color;
use serde::Deserialize;
use std::process::Command;

#[derive(Clone, PartialEq)]
pub struct Creds {
    pub access_token: String,
    pub expires_at_ms: i64,
    pub subscription: String,
    pub tier: String,
}

// Manual Debug that redacts the access token: the OAuth token must never reach
// a log or terminal, and a derived Debug would print it via any `{:?}`.
impl std::fmt::Debug for Creds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Creds")
            .field("access_token", &"[redacted]")
            .field("expires_at_ms", &self.expires_at_ms)
            .field("subscription", &self.subscription)
            .field("tier", &self.tier)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CredsError {
    Missing,
    Expired,
    Malformed(String),
}

#[derive(Deserialize)]
struct RawCredsFile {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<RawOauth>,
}

#[derive(Deserialize)]
struct RawOauth {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<i64>,
    #[serde(rename = "subscriptionType")]
    subscription_type: Option<String>,
    #[serde(rename = "rateLimitTier")]
    rate_limit_tier: Option<String>,
}

/// Parse the credentials file body. `now_ms` is injected for testability.
pub fn parse_credentials(text: &str, now_ms: i64) -> Result<Creds, CredsError> {
    let raw: RawCredsFile =
        serde_json::from_str(text).map_err(|e| CredsError::Malformed(e.to_string()))?;
    let o = raw
        .claude_ai_oauth
        .ok_or_else(|| CredsError::Malformed("no claudeAiOauth block".to_string()))?;
    let access_token = o
        .access_token
        .ok_or_else(|| CredsError::Malformed("no accessToken".to_string()))?;
    let expires_at_ms = o.expires_at.unwrap_or(0);
    if expires_at_ms <= now_ms {
        return Err(CredsError::Expired);
    }
    Ok(Creds {
        access_token,
        expires_at_ms,
        subscription: o.subscription_type.unwrap_or_default(),
        tier: o.rate_limit_tier.unwrap_or_default(),
    })
}

/// Path to the Claude Code credentials file.
fn creds_path() -> std::path::PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".claude")
        .join(".credentials.json")
}

/// Read and parse the local credentials. Missing/unreadable file maps to
/// `CredsError::Missing`.
pub fn read_credentials(now_ms: i64) -> Result<Creds, CredsError> {
    let text = std::fs::read_to_string(creds_path()).map_err(|_| CredsError::Missing)?;
    parse_credentials(&text, now_ms)
}

/// Current wall-clock time in epoch milliseconds (0 if the clock is before the epoch).
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowKind {
    Session,
    Weekly,
    /// A model-scoped weekly limit, carrying the model's display name (e.g.
    /// "Fable", "Opus"). Kept as a string so any model the API scopes shows up
    /// without a code change.
    Scoped(String),
}

impl WindowKind {
    pub fn label(&self) -> String {
        match self {
            WindowKind::Session => "session".to_string(),
            WindowKind::Weekly => "weekly".to_string(),
            WindowKind::Scoped(name) => name.to_lowercase(),
        }
    }

    /// Scoped (per-model) rows render indented under the overall limits.
    pub fn is_scoped(&self) -> bool {
        matches!(self, WindowKind::Scoped(_))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub kind: WindowKind,
    pub utilization: f64,
    pub resets_at: Option<i64>, // epoch seconds, UTC
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageSnapshot {
    pub windows: Vec<Window>,
}

#[derive(Deserialize)]
struct RawUsage {
    limits: Option<Vec<RawLimit>>,
}

#[derive(Deserialize)]
struct RawLimit {
    kind: Option<String>,
    percent: Option<f64>,
    resets_at: Option<serde_json::Value>,
    scope: Option<RawScope>,
}

#[derive(Deserialize)]
struct RawScope {
    model: Option<RawModel>,
}

#[derive(Deserialize)]
struct RawModel {
    display_name: Option<String>,
}

/// Normalize a `resets_at` value (epoch number, numeric string, or RFC3339
/// string) to epoch SECONDS. Millisecond epochs are divided down.
fn normalize_reset(v: Option<&serde_json::Value>) -> Option<i64> {
    let to_secs = |x: i64| if x > 1_000_000_000_000 { x / 1000 } else { x };
    match v {
        Some(serde_json::Value::Number(n)) => n.as_i64().map(to_secs),
        Some(serde_json::Value::String(s)) => s
            .parse::<i64>()
            .map(to_secs)
            .ok()
            .or_else(|| parse_rfc3339_utc(s)),
        _ => None,
    }
}

/// Days since 1970-01-01 for a civil (proleptic Gregorian) date.
/// Howard Hinnant's algorithm.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parse a `YYYY-MM-DDTHH:MM:SS...` prefix as UTC, returning epoch seconds.
/// Any timezone suffix is ignored (the endpoint emits UTC).
fn parse_rfc3339_utc(s: &str) -> Option<i64> {
    if s.len() < 19 {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let mo: i64 = s.get(5..7)?.parse().ok()?;
    let d: i64 = s.get(8..10)?.parse().ok()?;
    let h: i64 = s.get(11..13)?.parse().ok()?;
    let mi: i64 = s.get(14..16)?.parse().ok()?;
    let se: i64 = s.get(17..19)?.parse().ok()?;
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se)
}

/// Parse the usage response into an ordered snapshot. Reads the structured
/// `limits` array (session / weekly_all / weekly_scoped), so per-model limits
/// are model-agnostic: whatever model the API scopes (Fable, Opus, ...) is
/// labeled from its `display_name`. Entries with no percent, or an
/// unrecognized kind, are skipped (forward-compatible). Array order is
/// preserved (the API emits session, then weekly, then per-model).
pub fn parse_usage(bytes: &[u8]) -> Result<UsageSnapshot, String> {
    let raw: RawUsage = serde_json::from_slice(bytes).map_err(|e| format!("json: {e}"))?;
    let mut windows = Vec::new();
    for l in raw.limits.unwrap_or_default() {
        let Some(percent) = l.percent else { continue };
        let kind = match l.kind.as_deref() {
            Some("session") => WindowKind::Session,
            Some("weekly_all") => WindowKind::Weekly,
            Some("weekly_scoped") => {
                let name = l
                    .scope
                    .and_then(|s| s.model)
                    .and_then(|m| m.display_name)
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "scoped".to_string());
                WindowKind::Scoped(name)
            }
            _ => continue,
        };
        windows.push(Window {
            kind,
            utilization: percent,
            resets_at: normalize_reset(l.resets_at.as_ref()),
        });
    }
    Ok(UsageSnapshot { windows })
}

/// A fixed-width gauge bar: filled blocks for the used fraction, light blocks
/// for the rest. Utilization is a percent (0..=100), clamped.
pub fn bar_string(util: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let frac = (util / 100.0).clamp(0.0, 1.0);
    let filled = ((frac * width as f64).round() as usize).min(width);
    let mut s = String::with_capacity(width * 3);
    for _ in 0..filled {
        s.push('█');
    }
    for _ in 0..(width - filled) {
        s.push('░');
    }
    s
}

/// Bar color by utilization: sage below 50%, amber from 50% through 80%,
/// magenta above 80%.
pub fn util_color(util: f64) -> Color {
    if util > 80.0 {
        theme::magenta()
    } else if util >= 50.0 {
        theme::amber()
    } else {
        theme::sage()
    }
}

/// Coarse countdown text. Non-positive means the window has reset.
pub fn fmt_reset(remaining_secs: i64) -> String {
    if remaining_secs <= 0 {
        return "now".to_string();
    }
    let d = remaining_secs / 86400;
    let h = (remaining_secs % 86400) / 3600;
    let m = (remaining_secs % 3600) / 60;
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// Title text like "max · 20x" from the subscription type and rate-limit tier.
/// The tier's last underscore-separated segment is the human multiplier.
pub fn header_label(subscription: &str, tier: &str) -> String {
    let short = tier.rsplit('_').next().unwrap_or("").trim();
    match (subscription.is_empty(), short.is_empty()) {
        (false, false) => format!("{subscription} · {short}"),
        (false, true) => subscription.to_string(),
        (true, false) => short.to_string(),
        (true, true) => "claude".to_string(),
    }
}

const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// Fetch the live usage report. Network is isolated here (curl subprocess,
/// same approach as the weather panel). `--fail` makes curl exit non-zero on
/// any HTTP 4xx/5xx (expired token, rate limit), surfacing as an Err.
/// The bearer token alone returns 200; no extra headers.
pub fn fetch(token: &str) -> Result<UsageSnapshot, String> {
    let auth = format!("Authorization: Bearer {token}");
    let out = Command::new("curl")
        .args(["-sf", "--max-time", "10", "-H", &auth, USAGE_URL])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("curl exited {}", out.status));
    }
    parse_usage(&out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREDS_OK: &str = r#"{"claudeAiOauth":{"accessToken":"tok-abc","expiresAt":2000,"subscriptionType":"max","rateLimitTier":"default_claude_max_20x"}}"#;

    #[test]
    fn parse_credentials_reads_fields() {
        let c = parse_credentials(CREDS_OK, 1000).unwrap();
        assert_eq!(c.access_token, "tok-abc");
        assert_eq!(c.expires_at_ms, 2000);
        assert_eq!(c.subscription, "max");
        assert_eq!(c.tier, "default_claude_max_20x");
    }

    #[test]
    fn creds_debug_redacts_token() {
        let c = parse_credentials(CREDS_OK, 1000).unwrap();
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("tok-abc"), "Debug must not leak the token");
        assert!(dbg.contains("[redacted]"));
    }

    #[test]
    fn parse_credentials_expired_when_past() {
        assert_eq!(parse_credentials(CREDS_OK, 3000), Err(CredsError::Expired));
    }

    #[test]
    fn parse_credentials_malformed_json() {
        assert!(matches!(
            parse_credentials("{not json", 0),
            Err(CredsError::Malformed(_))
        ));
    }

    #[test]
    fn parse_credentials_missing_oauth_block() {
        assert!(matches!(
            parse_credentials("{}", 0),
            Err(CredsError::Malformed(_))
        ));
    }

    // Captured from GET /api/oauth/usage (2026-07). The `limits` array is the
    // model-agnostic source: session, weekly_all, and per-model weekly_scoped
    // (here Fable). resets_at is ISO with fractional seconds + offset.
    const SAMPLE_USAGE: &str = r#"{
        "five_hour": {"utilization": 4, "resets_at": "2026-07-22T20:40:00.336476+00:00"},
        "limits": [
            {"kind": "session", "group": "session", "percent": 4, "severity": "normal", "resets_at": "2026-07-22T20:40:00.336476+00:00", "scope": null, "is_active": false},
            {"kind": "weekly_all", "group": "weekly", "percent": 48, "severity": "normal", "resets_at": "2026-07-24T00:00:00.336532+00:00", "scope": null, "is_active": true},
            {"kind": "weekly_scoped", "group": "weekly", "percent": 39, "severity": "normal", "resets_at": "2026-07-24T00:00:00.336779+00:00", "scope": {"model": {"id": null, "display_name": "Fable"}}, "is_active": false}
        ],
        "spend": {}
    }"#;

    #[test]
    fn parse_usage_reads_session_weekly_and_scoped_model() {
        let snap = parse_usage(SAMPLE_USAGE.as_bytes()).unwrap();
        let labels: Vec<String> = snap.windows.iter().map(|w| w.kind.label()).collect();
        assert_eq!(labels, vec!["session", "weekly", "fable"]);
        assert_eq!(snap.windows[0].utilization, 4.0);
        assert_eq!(snap.windows[2].utilization, 39.0);
        assert!(snap.windows[2].kind.is_scoped());
        assert!(!snap.windows[0].kind.is_scoped());
        // 2026-07-24T00:00:00Z == 1784851200 (fractional seconds + offset ignored).
        assert_eq!(snap.windows[1].resets_at, Some(1784851200));
    }

    #[test]
    fn parse_usage_scoped_uses_model_display_name() {
        let json = r#"{"limits":[{"kind":"weekly_scoped","percent":12,"scope":{"model":{"display_name":"Opus"}}}]}"#;
        let snap = parse_usage(json.as_bytes()).unwrap();
        assert_eq!(snap.windows[0].kind, WindowKind::Scoped("Opus".to_string()));
        assert_eq!(snap.windows[0].kind.label(), "opus");
    }

    #[test]
    fn parse_usage_scoped_without_model_name_falls_back() {
        let json = r#"{"limits":[{"kind":"weekly_scoped","percent":5,"scope":null}]}"#;
        let snap = parse_usage(json.as_bytes()).unwrap();
        assert_eq!(snap.windows[0].kind, WindowKind::Scoped("scoped".to_string()));
    }

    #[test]
    fn parse_usage_skips_unknown_kind_and_null_percent() {
        let json = r#"{"limits":[
            {"kind":"session","percent":10},
            {"kind":"weekly_all","percent":null},
            {"kind":"some_future_kind","percent":50}
        ]}"#;
        let snap = parse_usage(json.as_bytes()).unwrap();
        assert_eq!(snap.windows.len(), 1);
        assert_eq!(snap.windows[0].kind, WindowKind::Session);
    }

    #[test]
    fn parse_usage_missing_limits_is_empty() {
        let snap = parse_usage(br#"{"five_hour":{"utilization":5}}"#).unwrap();
        assert!(snap.windows.is_empty());
    }

    #[test]
    fn parse_usage_accepts_epoch_number_resets() {
        let json = r#"{"limits":[{"kind":"session","percent":5,"resets_at":1781978400}]}"#;
        let snap = parse_usage(json.as_bytes()).unwrap();
        assert_eq!(snap.windows[0].resets_at, Some(1781978400));
    }

    #[test]
    fn parse_usage_malformed_json_errors() {
        assert!(parse_usage(b"{not json").is_err());
    }

    #[test]
    fn window_labels() {
        assert_eq!(WindowKind::Session.label(), "session");
        assert_eq!(WindowKind::Weekly.label(), "weekly");
        assert_eq!(WindowKind::Scoped("Fable".to_string()).label(), "fable");
    }

    #[test]
    fn rfc3339_to_epoch() {
        assert_eq!(parse_rfc3339_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339_utc("2000-01-01T00:00:00Z"), Some(946684800));
        assert_eq!(
            parse_rfc3339_utc("2026-06-20T18:00:00.513591+00:00"),
            Some(1781978400)
        );
        assert_eq!(parse_rfc3339_utc("nope"), None);
    }

    #[test]
    fn bar_string_fills_proportionally() {
        assert_eq!(bar_string(0.0, 20), "░".repeat(20));
        assert_eq!(bar_string(100.0, 20), "█".repeat(20));
        assert_eq!(
            bar_string(50.0, 20),
            format!("{}{}", "█".repeat(10), "░".repeat(10))
        );
        assert_eq!(bar_string(150.0, 10), "█".repeat(10));
        assert_eq!(bar_string(50.0, 0), "");
    }

    #[test]
    fn util_color_thresholds() {
        let sage: Color = crate::theme::sage();
        let amber: Color = crate::theme::amber();
        let magenta: Color = crate::theme::magenta();
        assert_eq!(util_color(49.0), sage);
        assert_eq!(util_color(50.0), amber);
        assert_eq!(util_color(80.0), amber);
        assert_eq!(util_color(81.0), magenta);
    }

    #[test]
    fn fmt_reset_formats() {
        assert_eq!(fmt_reset(3 * 3600 + 12 * 60), "3h 12m");
        assert_eq!(fmt_reset(4 * 86400 + 6 * 3600), "4d 6h");
        assert_eq!(fmt_reset(12 * 60), "12m");
        assert_eq!(fmt_reset(0), "now");
        assert_eq!(fmt_reset(-5), "now");
    }

    #[test]
    fn header_label_formats() {
        assert_eq!(header_label("max", "default_claude_max_20x"), "max · 20x");
        assert_eq!(header_label("max", ""), "max");
        assert_eq!(header_label("", "default_claude_max_5x"), "5x");
        assert_eq!(header_label("", ""), "claude");
    }

    #[test]
    #[ignore = "hits the network; run with --ignored while logged into Claude Code"]
    fn live_fetch_smoke() {
        let creds = read_credentials(now_ms()).expect("logged in");
        let snap = fetch(&creds.access_token).expect("fetch ok");
        assert!(!snap.windows.is_empty());
    }
}
