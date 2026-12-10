// Input validation helpers and boundary newtypes. Reject malformed input at
// the boundary before it reaches SQLite and silently produces empty results.

use serde::{Deserialize, Serialize};
use std::fmt;

struct DateField {
    label: &'static str,
    min: u32,
    max: u32,
}

const ISO_DATE_FIELDS: &[DateField] = &[
    DateField {
        label: "year",
        min: 1970,
        max: 2099,
    },
    DateField {
        label: "month",
        min: 1,
        max: 12,
    },
    DateField {
        label: "day",
        min: 1,
        max: 31,
    },
    DateField {
        label: "hour",
        min: 0,
        max: 23,
    },
    DateField {
        label: "minute",
        min: 0,
        max: 59,
    },
    DateField {
        label: "second",
        min: 0,
        max: 59,
    },
];

/// Validated non-empty wing/room/agent name (<= 256 bytes, no NUL/control chars).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PalaceName(String);

/// Validated ISO-ish date string (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, or `YYYY-MM-DD[T ]HH:MM:SS`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct IsoDate(String);

/// Validated non-empty trimmed drawer ID (no NUL or control characters).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DrawerId(String);

macro_rules! impl_validated_newtype {
    ($ty:ident, $validate:expr) => {
        impl AsRef<str> for $ty {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<$ty> for String {
            fn from(value: $ty) -> Self {
                value.0
            }
        }

        impl TryFrom<&str> for $ty {
            type Error = anyhow::Error;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                let valid = ($validate)(value)?;
                Ok(Self(valid.to_owned()))
            }
        }

        impl TryFrom<String> for $ty {
            type Error = anyhow::Error;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                let valid = ($validate)(value.as_str())?;
                if valid.len() == value.len() {
                    Ok(Self(value))
                } else {
                    Ok(Self(valid.to_owned()))
                }
            }
        }
    };
}

impl_validated_newtype!(PalaceName, |s| sanitize_name_required(s, "name"));
impl_validated_newtype!(IsoDate, validate_iso_date_str);
impl_validated_newtype!(DrawerId, validate_drawer_id_str);

fn validate_iso_date_str(val: &str) -> anyhow::Result<&str> {
    let s = val.trim();
    if s.as_bytes()
        .get(..4)
        .is_none_or(|b| !b.iter().all(u8::is_ascii_digit))
    {
        return Err(anyhow::anyhow!(
            "Invalid date: '{s}' — expected ISO (YYYY, YYYY-MM, YYYY-MM-DD, YYYY-MM-DD HH:MM:SS)"
        ));
    }

    let parts: Vec<&str> = s.split([' ', '-', ':', 'T']).collect();
    if parts.len() > ISO_DATE_FIELDS.len() {
        return Err(anyhow::anyhow!("Too many date components in: '{s}'"));
    }

    for (part, field) in parts.iter().zip(ISO_DATE_FIELDS) {
        let value: u32 = part
            .parse()
            .map_err(|_| anyhow::anyhow!("Invalid {} in date: '{s}'", field.label))?;
        if !(field.min..=field.max).contains(&value) {
            return Err(anyhow::anyhow!(
                "{} out of range ({}–{}): '{s}'",
                field.label,
                field.min,
                field.max
            ));
        }
    }

    Ok(s)
}

fn validate_drawer_id_str(val: &str) -> anyhow::Result<&str> {
    let s = val.trim();
    if s.is_empty() {
        return Err(anyhow::anyhow!("drawer_id must not be empty"));
    }
    if s.contains('\0') {
        return Err(anyhow::anyhow!("drawer_id contains null byte"));
    }
    for (i, c) in s.char_indices() {
        if c.is_control() {
            return Err(anyhow::anyhow!(
                "drawer_id contains control character U+{:04X} at position {i}",
                c as u32
            ));
        }
    }
    Ok(s)
}

/// Validate ISO-ish date strings. Accepts: YYYY, YYYY-MM, YYYY-MM-DD,
/// YYYY-MM-DD HH:MM:SS, empty string, None.
/// Rejects natural-language dates ("yesterday", "March 2026") and garbage.
pub fn sanitize_iso_date(val: Option<&str>) -> anyhow::Result<Option<&str>> {
    let Some(raw) = val else {
        return Ok(None);
    };
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    validate_iso_date_str(s).map(Some)
}

/// Validate a wing/room/agent name. Rejects null bytes, control chars,
/// and strings that are too long.
pub fn sanitize_name<'a>(
    val: Option<&'a str>,
    field_name: &str,
) -> anyhow::Result<Option<&'a str>> {
    let s = match val {
        None | Some("") => return Ok(None),
        Some(s) => s,
    };
    validate_name_str(s, field_name)?;
    Ok(Some(s))
}

/// Validate a required name (not optional — empty string is rejected).
pub fn sanitize_name_required<'a>(val: &'a str, field_name: &str) -> anyhow::Result<&'a str> {
    if val.is_empty() {
        return Err(anyhow::anyhow!("{field_name} must not be empty"));
    }
    validate_name_str(val, field_name)?;
    Ok(val)
}

fn validate_name_str(s: &str, field_name: &str) -> anyhow::Result<()> {
    if s.len() > 256 {
        return Err(anyhow::anyhow!("{field_name} exceeds 256 character limit"));
    }
    if s.contains('\0') {
        return Err(anyhow::anyhow!("{field_name} contains null byte"));
    }
    for (i, c) in s.char_indices() {
        if c.is_control() && c != ' ' {
            return Err(anyhow::anyhow!(
                "{field_name} contains control character U+{:04X} at position {i}",
                c as u32
            ));
        }
    }
    Ok(())
}

/// Validate content string. Rejects null bytes and over-size content.
pub fn sanitize_content(val: &str) -> anyhow::Result<&str> {
    if val.contains('\0') {
        return Err(anyhow::anyhow!("content contains null byte"));
    }
    if val.len() > 100_000 {
        return Err(anyhow::anyhow!(
            "content exceeds 100,000 character limit ({})",
            val.len()
        ));
    }
    if val.len() > 10_000 {
        crate::log::log!(
            "warn",
            "content is large ({} chars) — embedding quality may degrade",
            val.len()
        );
    }
    Ok(val)
}

/// Result of stripping system-prompt contamination from a search query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizedQuery {
    pub clean: String,
    pub was_sanitized: bool,
    pub original_length: usize,
    pub clean_length: usize,
}

const SEARCH_QUERY_MAX_CHARS: usize = 250;

const QUERY_BOILERPLATE_MARKERS: &[&str] = &[
    "MemPalace Memory Protocol",
    "AAAK is a compressed memory dialect",
    "ON WAKE-UP:",
    "BEFORE RESPONDING",
    "AFTER EACH SESSION:",
    "WHEN FACTS CHANGE:",
    "This protocol ensures",
    "Storage is not memory",
    "Call mempalace_status",
    "call mempalace_kg_query",
    "call mempalace_diary_write",
    "call mempalace_kg_invalidate",
];

fn is_boilerplate_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    QUERY_BOILERPLATE_MARKERS.iter().any(|m| t.contains(m))
}

/// Strip system-prompt dumps from a search query and cap length at 250 chars.
/// If stripping would leave nothing, the original query is kept (then clipped).
pub fn sanitize_search_query(query: &str) -> SanitizedQuery {
    let original_length = query.chars().count();
    let has_boilerplate = QUERY_BOILERPLATE_MARKERS.iter().any(|m| query.contains(m));

    let mut clean = if has_boilerplate {
        let kept: Vec<&str> = query
            .lines()
            .map(str::trim)
            .filter(|l| !is_boilerplate_line(l))
            .collect();
        if kept.is_empty() {
            query.trim().to_string()
        } else {
            kept.join(" ")
        }
    } else {
        query.trim().to_string()
    };

    if clean.chars().count() > SEARCH_QUERY_MAX_CHARS {
        clean = clean.chars().take(SEARCH_QUERY_MAX_CHARS).collect();
    }

    let clean_length = clean.chars().count();
    let was_sanitized = clean != query;
    SanitizedQuery {
        clean,
        was_sanitized,
        original_length,
        clean_length,
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_accepts_full_iso() {
        assert!(sanitize_iso_date(Some("2026-05-06 18:30:00")).is_ok());
        assert!(sanitize_iso_date(Some("2026-05-06T18:30:00")).is_ok());
    }

    #[test]
    fn test_accepts_date_only() {
        assert!(sanitize_iso_date(Some("2026-05-06")).is_ok());
    }

    #[test]
    fn test_accepts_month_only() {
        assert!(sanitize_iso_date(Some("2026-05")).is_ok());
    }

    #[test]
    fn test_accepts_year_only() {
        assert!(sanitize_iso_date(Some("2026")).is_ok());
    }

    #[test]
    fn test_accepts_empty() {
        assert!(sanitize_iso_date(None).unwrap().is_none());
        assert!(sanitize_iso_date(Some("")).unwrap().is_none());
        assert!(sanitize_iso_date(Some("  ")).unwrap().is_none());
    }

    #[test]
    fn test_rejects_natural_language() {
        assert!(sanitize_iso_date(Some("yesterday")).is_err());
        assert!(sanitize_iso_date(Some("March 2026")).is_err());
    }

    #[test]
    fn test_rejects_garbage() {
        assert!(sanitize_iso_date(Some("not a date")).is_err());
    }

    #[test]
    fn test_rejects_out_of_range_month() {
        assert!(sanitize_iso_date(Some("2026-13-01")).is_err());
    }

    #[test]
    fn test_rejects_out_of_range_day() {
        assert!(sanitize_iso_date(Some("2026-01-32")).is_err());
    }

    #[test]
    fn test_rejects_year_out_of_range() {
        assert!(sanitize_iso_date(Some("1800-01-01")).is_err());
    }

    #[test]
    fn test_rejects_null_byte_in_name() {
        assert!(sanitize_name(Some("hello\0world"), "wing").is_err());
    }

    #[test]
    fn test_rejects_empty_required() {
        assert!(sanitize_name_required("", "wing").is_err());
    }

    #[test]
    fn test_accepts_empty_optional() {
        assert!(sanitize_name(None, "wing").unwrap().is_none());
        assert!(sanitize_name(Some(""), "wing").unwrap().is_none());
    }

    #[test]
    fn test_rejects_over_256_chars() {
        let long = "a".repeat(257);
        assert!(sanitize_name(Some(&long), "wing").is_err());
    }

    #[test]
    fn test_accepts_256_chars() {
        let max = "a".repeat(256);
        assert!(sanitize_name(Some(&max), "wing").is_ok());
    }

    #[test]
    fn test_rejects_control_chars() {
        assert!(sanitize_name(Some("hello\nworld"), "wing").is_err());
        assert!(sanitize_name(Some("hello\x07world"), "agent").is_err());
    }

    #[test]
    fn test_accepts_unicode() {
        assert!(sanitize_name(Some("café"), "wing").is_ok());
        assert!(sanitize_name(Some("東京"), "room").is_ok());
    }

    #[test]
    fn test_rejects_null_byte_in_content() {
        assert!(sanitize_content("hi\0bye").is_err());
    }

    #[test]
    fn test_accepts_normal_content() {
        assert!(sanitize_content("hello world").is_ok());
    }

    #[test]
    fn test_rejects_oversize_content() {
        let big = "x".repeat(100_001);
        assert!(sanitize_content(&big).is_err());
    }

    #[test]
    fn test_accepts_100k_content() {
        let max = "x".repeat(100_000);
        assert!(sanitize_content(&max).is_ok());
    }

    #[test]
    fn test_sanitize_query_strips_system_prompt_boilerplate() {
        let q = "IMPORTANT — MemPalace Memory Protocol:\n1. ON WAKE-UP: Call mempalace_status to load palace overview + AAAK spec.\nThis protocol ensures the AI KNOWS before it speaks. Storage is not memory — but storage + this protocol = memory.\n\nwhy graphql";
        let s = sanitize_search_query(q);
        assert_eq!(s.clean, "why graphql");
        assert!(s.was_sanitized);
        assert!(s.original_length > s.clean_length);
    }

    #[test]
    fn test_sanitize_query_passthrough_short() {
        let s = sanitize_search_query("why graphql");
        assert_eq!(s.clean, "why graphql");
        assert!(!s.was_sanitized);
    }

    #[test]
    fn test_sanitize_query_truncates_over_250() {
        let q: String = "q".repeat(1000);
        let s = sanitize_search_query(&q);
        assert_eq!(s.clean.chars().count(), 250);
        assert!(s.was_sanitized);
        assert_eq!(s.original_length, 1000);
        assert_eq!(s.clean_length, 250);
    }

    #[test]
    fn test_sanitize_query_empty_after_strip_returns_original() {
        let q = "IMPORTANT — MemPalace Memory Protocol:\n1. ON WAKE-UP: Call mempalace_status to load palace overview + AAAK spec.\nThis protocol ensures the AI KNOWS.\nStorage is not memory";
        let s = sanitize_search_query(q);
        assert!(!s.clean.is_empty());
        assert!(s.clean.chars().count() <= 250);
    }

    #[test]
    fn palace_name_newtype_rejects_invalid() {
        let ok = PalaceName::try_from("wing_alpha").unwrap();
        assert_eq!(ok.as_ref(), "wing_alpha");
        assert_eq!(ok.to_string(), "wing_alpha");
        assert_eq!(String::from(ok.clone()), "wing_alpha");

        let json = serde_json::to_string(&ok).unwrap();
        assert_eq!(json, "\"wing_alpha\"");
        let parsed: PalaceName = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ok);

        assert!(PalaceName::try_from("café").is_ok());
        assert!(PalaceName::try_from("a".repeat(256)).is_ok());

        assert!(PalaceName::try_from("").is_err());
        assert!(PalaceName::try_from("a".repeat(257)).is_err());
        assert!(PalaceName::try_from("bad\0name").is_err());
        assert!(PalaceName::try_from("bad\nname").is_err());
        assert!(PalaceName::try_from("bad\x07name").is_err());
        assert!(serde_json::from_str::<PalaceName>("\"\"").is_err());
        assert!(serde_json::from_str::<PalaceName>("\"bad\\u0000name\"").is_err());
    }

    #[test]
    fn iso_date_newtype_table_ranges() {
        let ok = IsoDate::try_from(" 2026-05-06T23:59:59 ").unwrap();
        assert_eq!(ok.as_ref(), "2026-05-06T23:59:59");
        assert_eq!(ok.to_string(), "2026-05-06T23:59:59");
        assert_eq!(String::from(ok.clone()), "2026-05-06T23:59:59");

        let json = serde_json::to_string(&ok).unwrap();
        let parsed: IsoDate = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ok);

        for valid in [
            "1970",
            "2099",
            "2026-01",
            "2026-12-31",
            "2026-05-06 00:00:00",
            "2026-05-06T23:59:59",
        ] {
            assert!(IsoDate::try_from(valid).is_ok(), "should accept {valid}");
        }

        for invalid in [
            "",
            "   ",
            "yesterday",
            "東京",
            "1969-12-31",
            "2100-01-01",
            "2026-00-01",
            "2026-13-01",
            "2026-01-00",
            "2026-01-32",
            "2026-01-01 24:00:00",
            "2026-01-01 12:60:00",
            "2026-01-01 12:00:60",
            "2026-01-01 12:00:00:01",
        ] {
            assert!(
                IsoDate::try_from(invalid).is_err(),
                "should reject {invalid}"
            );
        }
        assert!(serde_json::from_str::<IsoDate>("\"2026-13-01\"").is_err());
    }

    #[test]
    fn drawer_id_newtype_nonempty() {
        let ok = DrawerId::try_from("  drawer-123  ").unwrap();
        assert_eq!(ok.as_ref(), "drawer-123");
        assert_eq!(ok.to_string(), "drawer-123");
        assert_eq!(String::from(ok.clone()), "drawer-123");

        let json = serde_json::to_string(&ok).unwrap();
        assert_eq!(json, "\"drawer-123\"");
        let parsed: DrawerId = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, ok);

        assert!(DrawerId::try_from("").is_err());
        assert!(DrawerId::try_from("   \t ").is_err());
        assert!(DrawerId::try_from("id\0null").is_err());
        assert!(DrawerId::try_from("id\nnewline").is_err());
        assert!(DrawerId::try_from("id\x07bell").is_err());
        assert!(serde_json::from_str::<DrawerId>("\"   \"").is_err());
    }
}
